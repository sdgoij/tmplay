//! Playlist-file readers: M3U/M3U8, PLS, XSPF and WPL.
//!
//! These are tolerant readers, not validators. They extract the locations a
//! playlist names, in its own order, and resolve them against the playlist's
//! own location. Queue admission and filesystem walking remain in `playback`.

use std::path::Path;

use url::Url;

use crate::Location;

/// The formats a named playlist can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    M3u,
    Pls,
    Xspf,
    Wpl,
}

impl Kind {
    /// The format a file extension names, if any.
    pub fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        Self::from_extension(extension)
    }

    /// The format a location extension names, including remote URIs.
    pub fn from_location(location: &Location) -> Option<Self> {
        let extension = location.extension()?;
        Self::from_extension(&extension)
    }

    fn from_extension(extension: &str) -> Option<Self> {
        let known = |name: &str| extension.eq_ignore_ascii_case(name);
        if known("m3u") || known("m3u8") {
            Some(Self::M3u)
        } else if known("pls") {
            Some(Self::Pls)
        } else if known("xspf") {
            Some(Self::Xspf)
        } else if known("wpl") {
            Some(Self::Wpl)
        } else {
            None
        }
    }
}

/// The locations a playlist names, in its own order.
pub fn locations(kind: Kind, text: &str) -> Vec<String> {
    match kind {
        Kind::M3u => m3u(text),
        Kind::Pls => pls(text),
        Kind::Xspf => xspf(text),
        Kind::Wpl => wpl(text),
    }
}

/// Whether an `.m3u8` is an HLS manifest rather than a list of files.
pub fn is_stream_manifest(kind: Kind, text: &str) -> bool {
    kind == Kind::M3u
        && text.lines().any(|line| {
            line.trim_start()
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("#EXT-X-"))
        })
}

fn m3u(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_start_matches('\u{feff}').trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn pls(text: &str) -> Vec<String> {
    let mut numbered = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let lower = key.trim().to_ascii_lowercase();
        let Some(index) = lower.strip_prefix("file") else {
            continue;
        };
        let Ok(index) = index.parse::<u32>() else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() {
            numbered.push((index, value.to_owned()));
        }
    }
    numbered.sort_by_key(|(index, _)| *index);
    numbered.into_iter().map(|(_, value)| value).collect()
}

fn xspf(text: &str) -> Vec<String> {
    let mut locations = Vec::new();
    let mut rest = text;
    while let Some(start) = find_element(rest, "location") {
        let after = &rest[start..];
        let Some(open_end) = after.find('>') else {
            break;
        };
        let inside_tag = &after[..open_end];
        rest = &after[open_end + 1..];
        if inside_tag.ends_with('/') {
            continue;
        }
        let Some(close) = rest.find("</location>") else {
            break;
        };
        let value = cdata(rest[..close].trim());
        if !value.is_empty() {
            locations.push(value);
        }
        rest = &rest[close + "</location>".len()..];
    }
    locations
}

fn wpl(text: &str) -> Vec<String> {
    let mut sources = Vec::new();
    let mut rest = text;
    while let Some(start) = find_element(rest, "media") {
        let after = &rest[start..];
        let Some(open_end) = after.find('>') else {
            break;
        };
        let tag = &after[..open_end];
        rest = &after[open_end + 1..];
        if let Some(source) = attribute(tag, "src") {
            let source = unescape(source.trim());
            if !source.is_empty() {
                sources.push(source);
            }
        }
    }
    sources
}

/// Parses one playlist entry without a base location.
pub fn resolve(location: &str) -> Result<Location, String> {
    Location::parse(location)
}

/// Resolves one playlist entry against the playlist's own location.
///
/// Local relative entries join the playlist's directory. A relative entry in
/// a network playlist is joined with `url::Url`, preserving its scheme.
pub fn resolve_against(base: &Location, location: &str) -> Result<Location, String> {
    let parsed = Location::parse(location)?;
    if parsed.uri().is_some() || parsed.local_path().is_some_and(|path| path.is_absolute()) {
        return Ok(parsed);
    }
    match base {
        Location::Path(path) | Location::File(path) => {
            let directory = path.parent().unwrap_or_else(|| Path::new("."));
            let path = parsed
                .local_path()
                .ok_or_else(|| "relative entry is not a local path".to_owned())?;
            Ok(Location::Path(directory.join(path)))
        }
        Location::Http(uri) | Location::Https(uri) => {
            let base = Url::parse(uri).map_err(|error| format!("invalid playlist location: {error}"))?;
            let joined = base
                .join(location.trim())
                .map_err(|error| format!("cannot resolve playlist entry: {error}"))?;
            match joined.scheme() {
                "http" => Ok(Location::Http(joined.to_string())),
                "https" => Ok(Location::Https(joined.to_string())),
                "file" => Location::parse(joined.as_ref()),
                scheme => Err(format!("unsupported playlist entry scheme {scheme}")),
            }
        }
    }
}

/// The byte index of `<name` when the next character makes it a whole tag
/// name, not the start of a longer one.
fn find_element(text: &str, name: &str) -> Option<usize> {
    let needle = format!("<{name}");
    let mut offset = 0;
    while let Some(position) = text[offset..].find(&needle) {
        let start = offset + position;
        let after = start + needle.len();
        let boundary = text[after..].chars().next();
        if matches!(boundary, None | Some('>') | Some('/')) || boundary.is_some_and(char::is_whitespace) {
            return Some(start);
        }
        offset = after;
    }
    None
}

/// An XML attribute value from an opening tag's text, without entities
/// decoded. The tag is not parsed: the attribute must follow whitespace and be
/// followed by whitespace or `=`.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut search = 1;
    while let Some(position) = tag.get(search..)?.find(name) {
        let start = search + position;
        let ends = start + name.len();
        let before = tag[..start].chars().next_back();
        let after = tag[ends..].chars().next();
        let boundary_before = before.is_some_and(char::is_whitespace);
        let boundary_after = after.is_some_and(|character| character.is_whitespace() || character == '=');
        if boundary_before && boundary_after {
            let rest = tag[ends..].trim_start();
            let rest = rest.strip_prefix('=')?.trim_start();
            let quote = rest.chars().next()?;
            if quote != '"' && quote != '\'' {
                return None;
            }
            let value = &rest[quote.len_utf8()..];
            let end = value.find(quote)?;
            return Some(&value[..end]);
        }
        search = ends;
    }
    None
}

fn cdata(text: &str) -> String {
    let inner = text
        .strip_prefix("<![CDATA[")
        .and_then(|text| text.strip_suffix("]]>"))
        .unwrap_or(text);
    unescape(inner.trim())
}

/// Decodes the five XML entities and numeric character references. Anything
/// unrecognised is kept verbatim, so a malformed document still names a path.
fn unescape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        result.push_str(&rest[..position]);
        rest = &rest[position..];
        let Some(end) = rest.find(';') else {
            break;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|decimal| decimal.parse::<u32>().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(character) => result.push(character),
            None => result.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn an_extension_names_a_format_without_regard_to_case() {
        assert_eq!(Kind::from_path(Path::new("a.m3u")), Some(Kind::M3u));
        assert_eq!(Kind::from_path(Path::new("a.M3U8")), Some(Kind::M3u));
        assert_eq!(Kind::from_path(Path::new("a.pls")), Some(Kind::Pls));
        assert_eq!(Kind::from_path(Path::new("a.XSPF")), Some(Kind::Xspf));
        assert_eq!(Kind::from_path(Path::new("a.wpl")), Some(Kind::Wpl));
        assert_eq!(Kind::from_path(Path::new("a.mp4")), None);
        assert_eq!(Kind::from_path(Path::new("no-extension")), None);
    }

    #[test]
    fn an_m3u_takes_every_line_that_is_not_a_tag() {
        let text = "\u{feff}#EXTM3U\r\n#EXTINF:3,Title\r\none.mp3\r\n\r\n# a comment\ntwo.mp3\r\n";
        assert_eq!(m3u(text), vec!["one.mp3", "two.mp3"]);
    }

    #[test]
    fn an_hls_manifest_is_one_stream_not_a_segment_queue() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nseg0.ts\n#EXT-X-ENDLIST\n";
        assert!(is_stream_manifest(Kind::M3u, text));
        assert!(!is_stream_manifest(Kind::M3u, "#EXTM3U\none.mp3\n"));
        assert!(!is_stream_manifest(Kind::Pls, "#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn a_pls_takes_file_entries_in_their_index_order() {
        let text = "\
[playlist]\n\
Title1=Second\n\
File2=second.mp3\n\
Length2=10\n\
File1 = first.mp3\n\
NumberOfEntries=2\n\
file3=third.mp3\n";
        assert_eq!(pls(text), vec!["first.mp3", "second.mp3", "third.mp3"]);
    }

    #[test]
    fn an_xspf_takes_location_text_decoded() {
        let text = r#"<?xml version="1.0"?>
<playlist version="1" xmlns="http://xspf.org/ns/0/">
  <trackList>
    <track><location>one%20two.mp3</location></track>
    <track><location>file:///music/a&amp;b.mp3</location></track>
    <track><location/></track>
  </trackList>
</playlist>"#;
        assert_eq!(xspf(text), vec!["one%20two.mp3", "file:///music/a&b.mp3"]);
    }

    #[test]
    fn an_xspf_reads_a_cdata_location() {
        let text = "<trackList><track><location><![CDATA[a&b.mp3]]></location></track></trackList>";
        assert_eq!(xspf(text), vec!["a&b.mp3"]);
    }

    #[test]
    fn a_wpl_takes_every_media_source() {
        let text = r#"<?wpl version="1.0"?>
<smil>
  <body>
    <seq>
      <media src="one.mp3"/>
      <media src='two &amp; three.mp3'/>
      <media title="src" src="four.mp3" />
    </seq>
  </body>
</smil>"#;
        assert_eq!(wpl(text), vec!["one.mp3", "two & three.mp3", "four.mp3"]);
    }

    #[test]
    fn a_local_entry_stays_a_path() {
        assert_eq!(
            resolve("music/a.mp3").expect("a path"),
            Location::Path(PathBuf::from("music/a.mp3"))
        );
        assert_eq!(
            resolve(r"C:\music\a.mp3").expect("a path"),
            Location::Path(PathBuf::from(r"C:\music\a.mp3"))
        );
    }

    #[test]
    fn a_network_entry_keeps_its_scheme() {
        assert_eq!(
            resolve("https://example.invalid/a.mp3").expect("a network entry"),
            Location::Https("https://example.invalid/a.mp3".to_owned())
        );
    }

    #[test]
    fn a_file_uri_is_percent_decoded() {
        let location = resolve("file:///music/one%20two.mp3").expect("a file URI");
        assert!(
            location
                .local_path()
                .expect("a local path")
                .to_string_lossy()
                .ends_with("music/one two.mp3")
        );
        let location = resolve("file://localhost/music/a.mp3").expect("a localhost URI");
        assert!(
            location
                .local_path()
                .expect("a local path")
                .to_string_lossy()
                .ends_with("music/a.mp3")
        );
    }

    #[test]
    fn a_file_uri_with_a_remote_authority_is_rejected() {
        let reason = resolve("file://server/share/a.mp3").expect_err("a remote authority");
        assert!(reason.contains("server"), "{reason}");
    }

    #[test]
    fn relative_entries_resolve_against_the_playlist() {
        let base = Location::from_path(Path::new("music/list.m3u"));
        assert_eq!(
            resolve_against(&base, "first.mp3").expect("a local entry"),
            Location::Path(PathBuf::from("music/first.mp3"))
        );
        let base = Location::Https("https://example.invalid/list.m3u".to_owned());
        assert_eq!(
            resolve_against(&base, "segment.mp4").expect("a network entry"),
            Location::Https("https://example.invalid/segment.mp4".to_owned())
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_file_uri_drive_letter_loses_its_root_slash() {
        let location = resolve("file:///C:/music/a%20b.mp3").expect("a drive URI");
        assert_eq!(location, Location::File(PathBuf::from("C:/music/a b.mp3")));
    }
}
