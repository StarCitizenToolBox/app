//! itch.io. A game's page (`<maker>.itch.io/<game>`), or the download page a purchase or a "No
//! thanks, just take me to the downloads" leads to (`<maker>.itch.io/<game>/download/<key>`),
//! gives no address of a file: its Download button asks the site for one
//! (`POST <maker>.itch.io/<game>/file/<upload>`, answered `{"url": …}`), and the browser downloads
//! that. The address is signed for 60 seconds: every request made after that is answered 403, so a
//! download that asks for another part of the file later (its connections split, reconnect or
//! come back after a pause) stopped there.
//!
//! The page comes from the browser: the tab the download was started from (`Options::page`; the
//! Referer is the site's address alone). It is the address's origin (`sites::origin`), with the
//! file's number, which the signed address holds, in its fragment. Asked again, it is read as its
//! own button reads it: the page's token and, on a purchase's page, its key. What the page gives
//! nobody without a purchase, MDM isn't given either.
//!
//! Learned from itch.io's public pages, the request its button makes and the answers it gave for a
//! free asset pack (2026-12-24). Pure functions over addresses and text, asked by `download`
//! through `sites`.

use url::Url;

use super::Refusal;
use crate::html;

/// The site's name, as the interface says it.
pub(crate) const SITE: &str = "itch.io";
/// The fragment of an origin's address, before the file's number (never sent to a server).
const UPLOAD: &str = "mdm-upload-";

fn host_of(url: &Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https")
        .then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

/// A maker's own host (`<maker>.itch.io`), whose pages are the games', never a look-alike.
fn is_maker(url: &Url) -> bool {
    host_of(url).is_some_and(|h| {
        h.strip_suffix(".itch.io").is_some_and(|maker| {
            !maker.is_empty()
                && maker != "www"
                && maker
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    })
}

fn is_number(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// The file's number in a signed address of itch.io's storage
/// (`itchio-mirror.<account>.r2.cloudflarestorage.com/upload2/game/<game>/<file>?X-Amz-…`).
fn upload(url: &Url) -> Option<&str> {
    let host = host_of(url)?;
    if !(host.starts_with("itchio-mirror.") && host.ends_with(".r2.cloudflarestorage.com")) {
        return None;
    }
    let parts: Vec<&str> = url.path_segments()?.collect();
    match parts.as_slice() {
        [_, "game", game, file] if is_number(game) && is_number(file) => Some(file),
        _ => None,
    }
}

/// The game a page is about: its name in the address (`/<game>`, `/<game>/download/<key>`).
fn game(page: &Url) -> Option<&str> {
    if !is_maker(page) {
        return None;
    }
    page.path_segments()?.next().filter(|g| !g.is_empty())
}

/// The page that gives `url`, a signed address of a file, again: the first of `pages` that is a
/// game's, with the file's number in its fragment ([`file_of`]).
pub(crate) fn origin(url: &Url, pages: &[Url]) -> Option<Url> {
    let file = upload(url)?;
    let mut page = pages.iter().find(|p| game(p).is_some())?.clone();
    page.set_fragment(Some(&format!("{UPLOAD}{file}")));
    Some(page)
}

/// A signed address of a file expires (`Error::LinkExpired`).
pub(crate) fn expiring(url: &Url) -> bool {
    upload(url).is_some()
}

/// The file's number an [`origin`] names; None for any other address.
pub(crate) fn file_of(page: &Url) -> Option<&str> {
    game(page)?;
    page.fragment()?
        .strip_prefix(UPLOAD)
        .filter(|f| is_number(f))
}

/// A game's page without the key of a purchase or of an unlisted page in its address: the game's
/// own page (`/<game>`). None when `url` holds none.
pub(crate) fn without_key(url: &Url) -> Option<Url> {
    let game = game(url)?;
    let download = url.path_segments()?.nth(1) == Some("download");
    if !download && url.query().is_none() {
        return None;
    }
    let mut page = url.clone();
    page.set_path(&format!("/{game}"));
    page.set_query(None);
    Some(page)
}

/// What the Download button of `page` (answered at `at`) asks for the file number `file`: where
/// to post it, and the form. None when `at` isn't a game's page.
pub(crate) fn request(at: &Url, page: &str, file: &str) -> Option<(Url, String)> {
    let game = game(at)?;
    let mut ask = at.clone();
    ask.set_fragment(None);
    ask.set_path(&format!("/{game}/file/{file}"));
    let button = button(page);
    let given = |name: &str| match button.as_ref()?.get(name)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    ask.query_pairs_mut()
        .clear()
        .append_pair("source", "game_download")
        .extend_pairs(
            ["key", "bundle_id"]
                .iter()
                .filter_map(|n| Some((n, given(n)?))),
        );
    let token = html::tags(page, "meta")
        .find(|(_, tag)| html::attribute(tag, "name").as_deref() == Some("csrf_token"))
        .and_then(|(_, tag)| html::attribute(tag, "value"))
        .map(|v| html::decode(&v));
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(token.iter().map(|t| ("csrf_token", t)))
        .finish();
    Some((ask, form))
}

/// What a download page sets its button up with (`init_GameDownload('#…', {…})`): the purchase's
/// key among it. None on a page without it (a free game's own).
fn button(page: &str) -> Option<serde_json::Value> {
    let rest = &page[page.find("init_GameDownload(")?..];
    let object = &rest[rest.find('{')?..];
    serde_json::Deserializer::from_str(object)
        .into_iter()
        .next()?
        .ok()
}

/// The file's address in the answer to [`request`] (`{"url": …, "external": false}`); else why
/// not: a file on another site, or a page's refusal (`{"errors": […]}`), both for the browser.
pub(crate) fn read_answer(body: &[u8]) -> Result<Url, Refusal> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .filter(|v| v.get("external").and_then(|e| e.as_bool()) != Some(true))
        .and_then(|v| Url::parse(v.get("url")?.as_str()?).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| Refusal::NeedsBrowser {
            site: SITE.to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    const FILE: &str = "https://itchio-mirror.0123456789abcdef.r2.cloudflarestorage.com/upload2/game/2777629/10689517?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Date=20261224T031301Z&X-Amz-Expires=60&X-Amz-Signature=00";

    #[test]
    fn a_signed_address_is_given_again_by_its_games_page() {
        let tab = url("https://maker.itch.io/ui-pack/download/a%2Fb%3D");
        let site = url("https://maker.itch.io/");
        assert!(expiring(&url(FILE)));
        let page = origin(&url(FILE), &[site.clone(), tab.clone()]).unwrap();
        assert_eq!(file_of(&page), Some("10689517"));
        assert_eq!(page.path(), tab.path());
        assert_eq!(origin(&url(FILE), &[site]), None, "no game named");
        assert_eq!(file_of(&tab), None);
        for other in [
            "https://itch.io/ui-pack",
            "https://www.itch.io/ui-pack",
            "https://maker.itch.io.example/ui-pack",
            "https://notitch.io/ui-pack",
            "ftp://maker.itch.io/ui-pack",
        ] {
            assert_eq!(origin(&url(FILE), &[url(other)]), None, "{other}");
        }
        for other in [
            "https://bucket.0123456789abcdef.r2.cloudflarestorage.com/upload2/game/1/2",
            "https://itchio-mirror.example.com/upload2/game/1/2",
            "https://itchio-mirror.0123456789abcdef.r2.cloudflarestorage.com/upload2/game/1/x",
            "https://itchio-mirror.0123456789abcdef.r2.cloudflarestorage.com/game/1",
        ] {
            assert!(!expiring(&url(other)), "{other}");
            assert_eq!(
                origin(&url(other), std::slice::from_ref(&tab)),
                None,
                "{other}"
            );
        }
    }

    #[test]
    fn a_page_is_handed_on_without_its_key() {
        let clean = |s: &str| without_key(&url(s)).map(|u| u.to_string());
        let game = "https://maker.itch.io/ui-pack";
        for keyed in ["/download/a%2Fb%3D", "/download/abc?x=1", "?secret=abc"] {
            assert_eq!(clean(&format!("{game}{keyed}")).as_deref(), Some(game));
        }
        for other in [
            game,
            "https://maker.itch.io/ui-pack/devlog/1/news",
            "https://example.com/ui-pack/download/abc",
            FILE,
        ] {
            assert_eq!(clean(other), None, "{other}");
        }
    }

    #[test]
    fn the_button_is_asked_as_the_page_asks_it() {
        let at = url("https://maker.itch.io/ui-pack/download/abc?x=1#mdm-upload-7");
        let free = r#"<meta name="csrf_token" value="a+b&amp;c" /><script>init_GameDownload('#game_download_1', {"game":{"id":1,"slug":"ui-pack"},"show_download_lightbox":true});init_Header('#h', {"key":"no"});</script>"#;
        let (to, form) = request(&at, free, "7").unwrap();
        assert_eq!(
            to.as_str(),
            "https://maker.itch.io/ui-pack/file/7?source=game_download"
        );
        assert_eq!(form, "csrf_token=a%2Bb%26c");
        let bought = r#"init_GameDownload('#g', {"key":"a/1=","bundle_id":520,"game":{}});"#;
        let (to, form) = request(&at, bought, "7").unwrap();
        assert_eq!(
            to.query(),
            Some("source=game_download&key=a%2F1%3D&bundle_id=520")
        );
        assert_eq!(form, "");
        for cut in [
            "",
            "init_GameDownload(",
            "init_GameDownload('#g', {\"key\":",
        ] {
            let (to, _) = request(&at, cut, "7").unwrap();
            assert_eq!(to.query(), Some("source=game_download"), "{cut}");
        }
        assert_eq!(request(&url("https://itch.io/login"), free, "7"), None);
    }

    #[test]
    fn the_answer_gives_the_address_or_is_for_the_browser() {
        let given = format!(r#"{{"url":"{FILE}","external":false}}"#);
        assert_eq!(read_answer(given.as_bytes()), Ok(url(FILE)));
        for other in [
            r#"{"errors":["invalid key"]}"#,
            r#"{"url":"https://example.com/file","external":true}"#,
            r#"{"url":"javascript:void(0)","external":false}"#,
            "<!DOCTYPE html>",
        ] {
            assert!(
                matches!(
                    read_answer(other.as_bytes()),
                    Err(Refusal::NeedsBrowser { .. })
                ),
                "{other}"
            );
        }
    }
}
