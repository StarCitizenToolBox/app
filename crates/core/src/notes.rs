//! What a release says about itself, from the Markdown on its page.

#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    Heading(String),
    Item(String),
    Text(String),
}

/// The notes without what only leads to other pages: pictures, links to
/// download from, and headings with nothing left below them.
pub fn read(markdown: &str) -> Vec<Note> {
    let mut notes: Vec<Note> = Vec::new();
    for line in markdown.lines().map(str::trim).filter(|line| !line.is_empty() && !line.contains("](")) {
        let note = if line.starts_with('#') {
            if matches!(notes.last(), Some(Note::Heading(_))) {
                notes.pop();
            }
            Note::Heading(plain(line.trim_start_matches('#')))
        } else if let Some(item) = ["- ", "* ", "+ "].iter().find_map(|mark| line.strip_prefix(mark)) {
            Note::Item(plain(item))
        } else {
            Note::Text(plain(line))
        };
        notes.push(note);
    }
    if matches!(notes.last(), Some(Note::Heading(_))) {
        notes.pop();
    }
    notes
}

fn plain(text: &str) -> String {
    text.replace("**", "").replace('`', "").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_changed_is_left() {
        let page = "# 👇安装👇\r\n\r\n商店版： [![image](https://x/a)](https://y) \r\n备用： [SETUP.exe](https://z)\r\n\
            ### 本次更新\r\n- 新增：**键位绑定**\r\n* 修复：`unp4k`\r\n谢谢大家\r\n### 历史更新\r\n";
        let text = str::to_owned;
        let expected = [
            Note::Heading(text("本次更新")),
            Note::Item(text("新增：键位绑定")),
            Note::Item(text("修复：unp4k")),
            Note::Text(text("谢谢大家")),
        ];
        assert_eq!(read(page), expected);
        assert!(read("").is_empty());
    }
}
