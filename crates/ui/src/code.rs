//! Text to read, highlighted, folded and searched. Long ones too: only the
//! lines on screen are made.

use crate::i18n::t;
use crate::theme;
use memchr::memchr2;
use regex::RegexBuilder;
use rune::{
    Color, El, GrowthSpec, ScrollSpec, TextEdit, TextStyle, Tx, VirtualDocumentCopyRange, VirtualDocumentEndpoint, col,
    el, text,
};
use rune_kit::code_editor::toggle_fold;
use rune_kit::syntax::{Highlighter, Syntax, SyntaxTheme};
use rune_kit::{CodeEditor, CodeLayoutHandle, FindHighlightColors, FoldRange, Kit, SourceAnchor};
use std::ops::Range;
use std::sync::Arc;

/// The editor lays out the whole text at once, half a second for a megabyte.
/// Longer texts become a list of lines that only draws those on screen, without
/// folds.
const EDITOR_LIMIT: usize = 256 << 10;
/// Longer lines continue on a row of their own.
const MAX_ROW: usize = 2000;
const MAX_MATCHES: usize = 1000;

/// A text made ready, which takes a while for a long one and may happen on any
/// thread.
pub struct Source {
    text: Arc<str>,
    /// Of a text beyond [`EDITOR_LIMIT`].
    rows: Option<Arc<[Row]>>,
    folds: Vec<FoldRange>,
    language: Option<&'static str>,
}

impl Source {
    /// `language` is one of [`language`]'s.
    pub fn new(text: Arc<str>, language: Option<&'static str>) -> Self {
        let long = is_long(&text);
        let folds = if !long && matches!(language, Some("xml" | "json")) { folds(&text) } else { Vec::new() };
        Self { rows: long.then(|| rows(&text)), folds, language, text }
    }
}

/// Whether [`Source::new`] and [`find`] are better done on another thread.
pub fn is_long(text: &str) -> bool {
    text.len() > EDITOR_LIMIT
}

/// The language with this name, or of files with this suffix.
pub fn language(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "xml" | "mtl" => Some("xml"),
        "json" => Some("json"),
        "lua" => Some("lua"),
        "ini" | "cfg" => Some("ini"),
        _ => None,
    }
}

/// What is searched for.
#[derive(Clone, Default)]
pub struct Query {
    pub text: String,
    /// Upper and lower case are not the same.
    pub case: bool,
    /// The text is a regular expression. A wrong one finds nothing.
    pub regex: bool,
}

/// Where the text has the query, no more than [`MAX_MATCHES`]. Without `case` and
/// `regex` only ASCII letters are the same in any case.
pub fn find(text: &str, query: &Query) -> Vec<Range<usize>> {
    if query.regex {
        let regex = RegexBuilder::new(&query.text).case_insensitive(!query.case).multi_line(true).build();
        let Ok(regex) = regex else { return Vec::new() };
        let found = regex.find_iter(text).map(|found| found.range());
        return found.filter(|range| !range.is_empty()).take(MAX_MATCHES).collect();
    }
    let (text, case, query, mut found) = (text.as_bytes(), query.case, query.text.as_bytes(), Vec::new());
    let Some(&first) = query.first() else { return found };
    let (lower, upper) = if case { (first, first) } else { (first.to_ascii_lowercase(), first.to_ascii_uppercase()) };
    let same = |here: &[u8]| if case { here == query } else { here.eq_ignore_ascii_case(query) };
    let mut from = 0;
    while found.len() < MAX_MATCHES
        && let Some(at) = memchr2(lower, upper, &text[from..]).map(|at| from + at)
    {
        let end = at + query.len();
        from = at + 1;
        if text.get(at..end).is_some_and(same) {
            found.push(at..end);
            from = end;
        }
    }
    found
}

/// The open search of a text.
#[derive(Default)]
pub struct Find {
    pub text: TextEdit,
    pub case: bool,
    pub regex: bool,
}

impl Find {
    pub fn query(&self) -> Query {
        Query { text: self.text.text.as_str().into(), case: self.case, regex: self.regex }
    }
}

pub struct Code {
    /// Unique in its window.
    key: String,
    /// Empty for a long text.
    text: TextEdit,
    long: Option<Long>,
    language: Option<&'static str>,
    folds: Vec<FoldRange>,
    /// Open while there is something to type into.
    pub find: Option<Find>,
    matches: Vec<Range<usize>>,
    current: usize,
    layout: CodeLayoutHandle,
}

#[derive(Clone)]
struct Long {
    text: Arc<str>,
    rows: Arc<[Row]>,
}

struct Row {
    bytes: Range<usize>,
    /// Counted from 1; `None` where a line continues.
    number: Option<usize>,
}

fn rows(text: &str) -> Arc<[Row]> {
    let mut rows = Vec::new();
    let mut start = 0;
    for (number, line) in text.split('\n').enumerate() {
        let end = start + line.len();
        let (mut from, mut number) = (start, Some(number + 1));
        while end - from > MAX_ROW {
            let to = text.floor_char_boundary(from + MAX_ROW);
            rows.push(Row { bytes: from..to, number: number.take() });
            from = to;
        }
        rows.push(Row { bytes: from..end, number });
        start = end + 1;
    }
    rows.into()
}

impl Long {
    fn row_of(&self, byte: usize) -> usize {
        self.rows.partition_point(|row| row.bytes.end <= byte)
    }

    /// What a selection that may leave the screen copies.
    fn selected(&self, range: &VirtualDocumentCopyRange) -> Option<String> {
        let at = |end: &VirtualDocumentEndpoint| Some(self.rows.get(end.row_index())?.bytes.start + end.byte_offset());
        self.text.get(at(range.start())?..at(range.end())?).map(str::to_owned)
    }
}

impl Code {
    /// The language is that of the file's name.
    pub fn new(text: String, name: &str) -> Self {
        let suffix = name.rsplit('.').next().unwrap_or_default();
        Self::of("code", Source::new(text.into(), language(suffix)))
    }

    pub fn of(key: impl Into<String>, source: Source) -> Self {
        let Source { text, rows, folds, language } = source;
        let (text, long) = match rows {
            Some(rows) => (String::new(), Some(Long { text, rows })),
            None => (text.to_string(), None),
        };
        Self {
            key: key.into(),
            text: TextEdit::new(text),
            long,
            language,
            folds,
            find: None,
            matches: Vec::new(),
            current: 0,
            layout: CodeLayoutHandle::new(),
        }
    }

    /// A long text, to be searched on another thread.
    pub fn long(&self) -> Option<Arc<str>> {
        self.long.as_ref().map(|long| long.text.clone())
    }

    fn str(&self) -> &str {
        self.long.as_ref().map_or(self.text.text.as_str(), |long| &long.text)
    }

    pub fn can_fold(&self) -> bool {
        !self.folds.is_empty()
    }

    /// Folds everything, or unfolds it when something is folded. The outermost
    /// element stays open: the text would be a single line.
    pub fn fold_all(&mut self) {
        let fold = self.folds.iter().all(|fold| !fold.collapsed);
        let outermost = self.folds.iter().map(|fold| fold.start_line).min();
        for range in &mut self.folds {
            range.collapsed = fold && Some(range.start_line) != outermost;
        }
    }

    /// `3/12` for the search field.
    pub fn position(&self) -> String {
        let (current, total) = (if self.matches.is_empty() { 0 } else { self.current + 1 }, self.matches.len());
        format!("{current}/{total}{}", if total == MAX_MATCHES { "+" } else { "" })
    }

    /// Looks for what is typed and goes to the first match.
    pub fn search(&mut self, tx: &mut Tx) {
        self.look();
        self.go(0, tx);
    }

    pub fn look(&mut self) {
        let query = self.find.as_ref().map(Find::query).unwrap_or_default();
        self.matches = find(self.str(), &query);
        self.current = 0;
    }

    /// What [`find`] found elsewhere.
    pub fn found(&mut self, matches: Vec<Range<usize>>, tx: &mut Tx) {
        self.matches = matches;
        self.current = 0;
        self.go(0, tx);
    }

    /// Shows a line, counted from 1.
    pub fn go_to_line(&mut self, line: usize, tx: &mut Tx) {
        if let Some(long) = &self.long {
            let row = long.rows.partition_point(|row| row.number.is_none_or(|number| number < line));
            let row = row.min(long.rows.len().saturating_sub(1));
            return tx.scroll_center_in_instant(self.key.clone(), row.to_string());
        }
        self.show(line.saturating_sub(1), tx);
    }

    fn show(&mut self, line: usize, tx: &mut Tx) {
        for fold in &mut self.folds {
            fold.collapsed &= !fold.contains_body_line(line);
        }
        let anchor = SourceAnchor::at_line(line.saturating_sub(5));
        // The scroll bar puts its area around what scrolls.
        self.layout.scroll_to_anchor(tx, format!("{}/scroll-scroll-area/scroll", self.key), anchor);
    }

    /// Goes `step` matches on, around the ends.
    pub fn go(&mut self, step: isize, tx: &mut Tx) {
        if self.matches.is_empty() {
            return;
        }
        self.current = (self.current as isize + step).rem_euclid(self.matches.len() as isize) as usize;
        let start = self.matches[self.current].start;
        if let Some(long) = &self.long {
            return tx.scroll_center_in_instant(self.key.clone(), long.row_of(start).to_string());
        }
        self.show(self.text.line_of_byte(start), tx);
    }

    pub fn stop_search(&mut self) {
        self.find = None;
        self.matches.clear();
    }

    /// The text, `height` high. `access` and `read` find this in the window's
    /// state.
    pub fn view<S: 'static>(
        &self,
        k: &'static Kit,
        height: f32,
        access: impl Fn(&mut S) -> Option<&mut Self> + Clone + 'static,
        read: impl Fn(&S) -> Option<&Self> + 'static,
    ) -> El {
        let frame = el().key("editor").w_full().h(height).clip_rounded(theme::RADIUS);
        if let Some(long) = &self.long {
            return frame.child(long.view(&self.key, k, height, read));
        }
        let colors = FindHighlightColors::from_kit(k);
        let marks =
            self.matches.iter().enumerate().map(|(i, range)| colors.highlight(range.clone(), i == self.current));
        let folded = access.clone();
        let editor = CodeEditor::new(&self.text)
            .key(&self.key)
            .label(t::code::text())
            .read_only(true)
            .highlight_active_line(false)
            .syntax_theme(syntax(k))
            .language_opt(self.language.map(str::to_owned))
            .style(mono(k))
            .folds(&self.folds)
            .on_fold_toggle(move |app: &mut S, line, _| {
                if let Some(code) = folded(app) {
                    toggle_fold(&mut code.folds, line);
                }
            })
            .text_highlights(marks)
            .layout_handle(&self.layout)
            .scroll_bar(true)
            .plain()
            .height(height)
            // Without this, selecting and copying would not work.
            .on_edit_opt(move |app: &mut S| access(app).map(|code| &mut code.text));
        frame.child(editor.build(k))
    }

    /// A row of a long text.
    fn row(&self, k: &Kit, index: usize) -> El {
        let Some(row) = self.long.as_ref().and_then(|long| long.rows.get(index)) else { return el() };
        let content = self.str()[row.bytes.clone()].trim_end_matches('\r');
        let colors = FindHighlightColors::from_kit(k);
        let first = self.matches.partition_point(|found| found.end <= row.bytes.start);
        let marks = self.matches[first..].iter().enumerate();
        let marks = marks.take_while(|(_, found)| found.start < row.bytes.end).map(|(i, found)| {
            let start = found.start.saturating_sub(row.bytes.start);
            colors.highlight(start..(found.end - row.bytes.start).min(content.len()), first + i == self.current)
        });
        let number = row.number.map(|number| number.to_string()).unwrap_or_default();
        // Row by row: a comment over several lines is only coloured on its first.
        let spans = Highlighter::builtin().shared_spans(self.language, content, &syntax(k), 0);
        let content = text(content.to_owned())
            .font(mono(k))
            .color(theme::ink())
            .spans_shared(spans)
            .text_highlights(marks)
            .wrap_anywhere()
            .selectable(true);
        rune::row()
            .w_full()
            .gap(14.0)
            .pr(10.0)
            .child(text(number).font(mono(k)).color(theme::faint()).w(64.0).align(rune::Align::End))
            .child(content.key("text").grow(1.0).min_w(0.0))
    }
}

impl Long {
    fn view<S: 'static>(
        &self,
        key: &str,
        k: &'static Kit,
        height: f32,
        read: impl Fn(&S) -> Option<&Code> + 'static,
    ) -> El {
        let long = self.clone();
        let rows = col()
            .key("lines")
            .w_full()
            .selection_group(true)
            .growth(GrowthSpec::default())
            .virtual_rows(
                self.rows.len(),
                20.0,
                |_: &S, i| i.to_string().into(),
                move |app: &S, i| read(app).map_or_else(el, |code| code.row(k, i)),
            )
            .virtual_rows_version(())
            .virtual_document_copy(1, move |range| long.selected(range));
        col().key(key.to_string()).w_full().h(height).py(8.0).scroll(ScrollSpec::default()).child(rows)
    }
}

fn mono(k: &Kit) -> TextStyle {
    TextStyle { size: 14.0, line_height: 20.0, ..k.ty.mono }
}

/// Visual Studio's colours, as in v3.
fn syntax(k: &Kit) -> SyntaxTheme {
    SyntaxTheme::from_kit(k)
        .with(Syntax::Keyword, Color::srgb(0x56_9CD6))
        .with(Syntax::Attribute, Color::srgb(0x9C_DCFE))
        .with(Syntax::Property, Color::srgb(0x9C_DCFE))
        .with(Syntax::String, Color::srgb(0xD6_9D85))
        .with(Syntax::Number, Color::srgb(0xB8_D7A3))
        .with(Syntax::Comment, Color::srgb(0x57_A64A))
}

/// From every line to the last line that is indented deeper, and the closing
/// line after it stays visible.
fn folds(text: &str) -> Vec<FoldRange> {
    let mut folds = Vec::new();
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut last = 0;
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        while let Some(&(above, start)) = open.last() {
            if above < indent {
                break;
            }
            if last > start {
                folds.push(FoldRange::expanded(start, last));
            }
            open.pop();
        }
        open.push((indent, number));
        last = number;
    }
    folds
        .extend(open.into_iter().filter(|&(_, start)| last > start).map(|(_, start)| FoldRange::expanded(start, last)));
    folds.sort_by_key(|fold| fold.start_line);
    folds
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const XML: &str = "<a>\n  <b>\n    <c/>\n    <c/>\n  </b>\n\n  <d/>\n</a>\n";

    #[test]
    fn folds_follow_the_indent() {
        assert_eq!(folds(XML), [FoldRange::expanded(0, 6), FoldRange::expanded(1, 3)]);
        assert_eq!(folds("a\nb\n"), []);
        assert_eq!(folds(""), []);
    }

    #[test]
    fn folding_all_keeps_the_outermost_open() {
        let mut code = Code::new(XML.to_owned(), "a.XML");
        code.fold_all();
        assert_eq!(code.folds.iter().map(|fold| fold.collapsed).collect::<Vec<_>>(), [false, true]);
        code.fold_all();
        assert!(code.folds.iter().all(|fold| !fold.collapsed));
        assert!(!Code::new("a\n  b".to_owned(), "a.txt").can_fold());
    }

    #[test]
    fn a_long_text_becomes_rows() {
        let long = "长".repeat(1500);
        let code = Code::new(format!("a\n{long}\n\n{}", "b\n".repeat(EDITOR_LIMIT / 2)), "a.ini");
        let rows = &code.long.as_ref().unwrap().rows;
        assert_eq!(rows[..5].iter().map(|row| row.number).collect::<Vec<_>>(), [Some(1), Some(2), None, None, Some(3)]);
        let pieces: String = rows[1..4].iter().map(|row| &code.str()[row.bytes.clone()]).collect();
        assert_eq!(pieces, long);
        assert!(rows.iter().all(|row| row.bytes.len() <= MAX_ROW));
        let long = code.long.as_ref().unwrap();
        assert_eq!((long.row_of(0), long.row_of(2), long.row_of(2 + 1999)), (0, 1, 2));
        assert!(!code.can_fold());
    }

    #[test]
    fn finds_text_in_any_case() {
        let mut code = Code::new("飞船 Gladius\ngladius".to_owned(), "a.txt");
        code.find = Some(Find { text: TextEdit::new("GLADIUS"), ..Find::default() });
        code.look();
        assert_eq!(code.matches, [7..14, 15..22]);
        assert_eq!(code.position(), "1/2");
        if let Some(find) = &mut code.find {
            find.case = true;
        }
        code.look();
        assert!(code.matches.is_empty());
        code.stop_search();
        let find = |text: &str, query: &str| find(text, &Query { text: query.into(), ..Query::default() });
        assert_eq!(find("aAaA", "aa"), [0..2, 2..4]);
        assert_eq!(find("航空 航", "航"), [0..3, 7..10]);
        assert!(find("abc", "").is_empty() && find("ab", "abc").is_empty());
        assert_eq!(find(&"x".repeat(5000), "X").len(), MAX_MATCHES);
    }

    #[test]
    fn finds_text_in_its_case_and_by_patterns() {
        let in_case = |text, query: &str| find(text, &Query { text: query.into(), case: true, regex: false });
        assert_eq!(in_case("aAaA", "A"), [1..2, 3..4]);
        let pattern = |text, query: &str, case| find(text, &Query { text: query.into(), case, regex: true });
        assert_eq!(pattern("Ship 12\nship 7", r"^ship \d+$", false), [0..7, 8..14]);
        assert_eq!(pattern("Ship 12\nship 7\nship 9", r"^ship \d+$", true), [8..14, 15..21]);
        // Nothing, or no pattern at all.
        assert!(pattern("abc", "x*", false).is_empty() && pattern("abc", "(", false).is_empty());
    }

    #[test]
    #[ignore = "takes a while; for times, with --release"]
    fn fifty_megabytes() {
        let line = "    <Ship name=\"Gladius\" mass=\"48958.3\"/>\n";
        let text: Arc<str> = line.repeat((50 << 20) / line.len()).into();
        let start = std::time::Instant::now();
        let source = Source::new(text.clone(), Some("xml"));
        eprintln!("{} rows in {:?}", source.rows.unwrap().len(), start.elapsed());
        for query in ["hornet", "ship nobody", "gladius"] {
            let start = std::time::Instant::now();
            eprintln!(
                "{query}: {} in {:?}",
                find(&text, &Query { text: query.into(), ..Query::default() }).len(),
                start.elapsed()
            );
        }
    }
}
