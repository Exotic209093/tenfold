//! Turn whatever someone pasted into the manifest URL to fetch.
//!
//! The owner's app hands out the page link (`https://<host>/<token>/`); the page and
//! `docs/sharing.md` also show the manifest link (`.../<token>/manifest.json`) and a
//! `tenfold fetch <url> <dir>` command. Any of these, with or without surrounding
//! quotes, spaces, angle brackets or a whole sentence around them, gives the same
//! manifest URL. A link without `https://` is taken as https.

use std::fmt;

/// Why a pasted text is not a usable link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    Empty,
    NotALink,
    /// A link with a scheme other than http or https (the scheme is inside).
    Scheme(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // A heading sentence, then what to do (the window shows them as such).
            LinkError::Empty => write!(
                f,
                "Paste a download link. Copy the link from your friend's message and paste it here."
            ),
            LinkError::NotALink => write!(
                f,
                "That doesn't look like a download link. Copy the whole link from your \
                 friend's message and try again."
            ),
            LinkError::Scheme(s) => write!(
                f,
                "This type of link isn't supported. Use the web link your friend sent you: \
                 it starts with https:// or http://, not {s}:."
            ),
        }
    }
}

impl std::error::Error for LinkError {}

const MANIFEST: &str = "manifest.json";

/// The manifest URL for a pasted page link, manifest link or fetch command.
pub fn manifest_url(input: &str) -> Result<String, LinkError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(LinkError::Empty);
    }
    let raw = extract(text)?;
    let (scheme, rest) = match raw.find("://") {
        Some(i) => (raw[..i].to_ascii_lowercase(), &raw[i + 3..]),
        None => ("https".to_string(), raw),
    };
    if scheme != "http" && scheme != "https" {
        return Err(LinkError::Scheme(scheme));
    }
    // Drop the fragment and the query: the store's files are addressed by path alone.
    let rest = &rest[..rest.find(['#', '?']).unwrap_or(rest.len())];
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if !valid_host(host) {
        return Err(LinkError::NotALink);
    }
    let path = if path.is_empty() { "/" } else { path };
    let path = if path.ends_with('/') {
        format!("{path}{MANIFEST}")
    } else {
        let (dir, last) = path.rsplit_once('/').unwrap_or(("", path));
        if last.eq_ignore_ascii_case(MANIFEST) {
            format!("{dir}/{MANIFEST}")
        } else if last.eq_ignore_ascii_case("index.html") {
            // The page itself.
            format!("{dir}/{MANIFEST}")
        } else {
            // `/<token>` without the slash: the server redirects it to the page.
            format!("{path}/{MANIFEST}")
        }
    };
    Ok(format!("{scheme}://{host}{path}"))
}

/// The link inside `text`: the first `http(s)://` word, else the whole text if it is
/// one word that looks like `host/...`.
fn extract(text: &str) -> Result<&str, LinkError> {
    let lower = text.to_ascii_lowercase();
    let start = ["https://", "http://"]
        .iter()
        .filter_map(|p| lower.find(p))
        .min();
    let word = match start {
        Some(i) => &text[i..],
        None => {
            if let Some(i) = lower.find("://") {
                // Some other scheme: report it.
                let scheme_start = text[..i]
                    .rfind(|c: char| !c.is_ascii_alphanumeric())
                    .map_or(0, |j| j + 1);
                return Err(LinkError::Scheme(lower[scheme_start..i].to_string()));
            }
            let t = text.trim_matches(|c: char| QUOTES.contains(c));
            if t.contains(char::is_whitespace) || !t.contains('.') {
                return Err(LinkError::NotALink);
            }
            t
        }
    };
    let end = word
        .find(|c: char| c.is_whitespace() || QUOTES.contains(c))
        .unwrap_or(word.len());
    // Sentence punctuation right after a link is not part of it.
    Ok(word[..end].trim_end_matches(['.', ',', ';', ':', ')', ']', '!']))
}

const QUOTES: &str = "\"'<>`\u{201c}\u{201d}\u{2018}\u{2019}";

/// `name.tld`, `localhost`, an IPv4 address or `[v6]`, with an optional port.
fn valid_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((addr, port)) => {
                return !addr.is_empty()
                    && addr.chars().all(|c| c.is_ascii_hexdigit() || c == ':')
                    && valid_port(port);
            }
            None => return false,
        },
        None => match host.rsplit_once(':') {
            Some((name, port)) if valid_port(&format!(":{port}")) => name,
            Some(_) => return false,
            None => host,
        },
    };
    !name.is_empty()
        && name.len() <= 253
        && name
            .split('.')
            .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        && (name.contains('.') || name.eq_ignore_ascii_case("localhost"))
}

fn valid_port(p: &str) -> bool {
    p.is_empty()
        || p.strip_prefix(':')
            .is_some_and(|n| !n.is_empty() && n.len() <= 5 && n.parse::<u16>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "https://quiet-river-1234.trycloudflare.com/AbC123xyz/";
    const MANIFEST_URL: &str = "https://quiet-river-1234.trycloudflare.com/AbC123xyz/manifest.json";

    #[test]
    fn page_and_manifest_links_agree() {
        for input in [
            PAGE,
            MANIFEST_URL,
            "https://quiet-river-1234.trycloudflare.com/AbC123xyz",
            "https://quiet-river-1234.trycloudflare.com/AbC123xyz/index.html",
            "https://quiet-river-1234.trycloudflare.com/AbC123xyz/MANIFEST.JSON",
            "HTTPS://quiet-river-1234.trycloudflare.com/AbC123xyz/",
            "  https://quiet-river-1234.trycloudflare.com/AbC123xyz/  \n",
            "\"https://quiet-river-1234.trycloudflare.com/AbC123xyz/\"",
            "<https://quiet-river-1234.trycloudflare.com/AbC123xyz/>",
            "https://quiet-river-1234.trycloudflare.com/AbC123xyz/#top",
            "https://quiet-river-1234.trycloudflare.com/AbC123xyz/?utm=x",
            "quiet-river-1234.trycloudflare.com/AbC123xyz/",
            "Here is the link: https://quiet-river-1234.trycloudflare.com/AbC123xyz/. Enjoy!",
            "tenfold fetch https://quiet-river-1234.trycloudflare.com/AbC123xyz/manifest.json D:\\game",
            "\u{201c}https://quiet-river-1234.trycloudflare.com/AbC123xyz/\u{201d}",
        ] {
            assert_eq!(manifest_url(input).as_deref(), Ok(MANIFEST_URL), "{input:?}");
        }
    }

    #[test]
    fn local_and_plain_http() {
        assert_eq!(
            manifest_url("http://127.0.0.1:8080/tok/").unwrap(),
            "http://127.0.0.1:8080/tok/manifest.json"
        );
        assert_eq!(
            manifest_url("http://localhost:8080").unwrap(),
            "http://localhost:8080/manifest.json"
        );
        assert_eq!(
            manifest_url("http://[::1]:9000/t/").unwrap(),
            "http://[::1]:9000/t/manifest.json"
        );
        assert_eq!(
            manifest_url("https://example.com/a/b/manifest.json").unwrap(),
            "https://example.com/a/b/manifest.json"
        );
    }

    #[test]
    fn rejects() {
        assert_eq!(manifest_url("   "), Err(LinkError::Empty));
        assert_eq!(manifest_url("hello there"), Err(LinkError::NotALink));
        assert_eq!(manifest_url("abc"), Err(LinkError::NotALink));
        assert_eq!(
            manifest_url("ftp://example.com/x/"),
            Err(LinkError::Scheme("ftp".into()))
        );
        assert_eq!(
            manifest_url("see file:///C:/x"),
            Err(LinkError::Scheme("file".into()))
        );
        assert_eq!(manifest_url("https://"), Err(LinkError::NotALink));
        assert_eq!(manifest_url("https://bad host/x"), Err(LinkError::NotALink));
        assert_eq!(manifest_url("https://a..b/x"), Err(LinkError::NotALink));
        assert_eq!(
            manifest_url("https://example.com:99999/x"),
            Err(LinkError::NotALink)
        );
        assert_eq!(
            manifest_url("https://user@example.com/x"),
            Err(LinkError::NotALink)
        );
        // Every error has a message for the user.
        for e in [
            LinkError::Empty,
            LinkError::NotALink,
            LinkError::Scheme("x".into()),
        ] {
            assert!(!e.to_string().is_empty());
        }
    }
}
