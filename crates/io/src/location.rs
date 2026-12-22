use std::fmt;
use std::path::{Path, PathBuf};

use url::Url;

/// A media resource named by a local path or a URI.
///
/// Plain paths and `file://` resources resolve to local paths. HTTP and HTTPS
/// retain their URI so playlist resolution does not lose the scheme.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Location {
    Path(PathBuf),
    File(PathBuf),
    Http(String),
    Https(String),
}

impl Location {
    pub fn from_path(path: &Path) -> Self {
        Self::Path(path.to_path_buf())
    }

    /// Parses a playlist entry without resolving it against another location.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("empty media location".to_owned());
        }
        let Some(scheme) = scheme(text) else {
            return Ok(Self::Path(PathBuf::from(text)));
        };
        if scheme.eq_ignore_ascii_case("file") {
            return file_uri(text).map(Self::File);
        }
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            Url::parse(text).map_err(|error| format!("invalid {scheme} location: {error}"))?;
            if scheme.eq_ignore_ascii_case("http") {
                return Ok(Self::Http(text.to_owned()));
            }
            return Ok(Self::Https(text.to_owned()));
        }
        Err(format!("unsupported media location scheme {scheme}"))
    }

    /// The local path for a path or `file://` location.
    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) | Self::File(path) => Some(path),
            Self::Http(_) | Self::Https(_) => None,
        }
    }

    /// A readable name for diagnostics and queue labels.
    pub fn display(&self) -> String {
        match self {
            Self::Path(path) | Self::File(path) => path.to_string_lossy().into_owned(),
            Self::Http(uri) | Self::Https(uri) => uri.clone(),
        }
    }

    /// The URI for a network location, if this is one.
    pub fn uri(&self) -> Option<&str> {
        match self {
            Self::Http(uri) | Self::Https(uri) => Some(uri),
            Self::Path(_) | Self::File(_) => None,
        }
    }

    /// Whether transport telemetry should be exposed for this location.
    /// Remote URIs and HLS manifests are transport-backed even when the
    /// manifest itself is a local file; plain local media is not.
    pub fn is_remote(&self) -> bool {
        self.uri().is_some()
            || self
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8"))
    }

    /// A container-probing extension, when the resource names one.
    pub fn extension(&self) -> Option<String> {
        match self {
            Self::Path(path) | Self::File(path) => path
                .extension()
                .and_then(|extension| extension.to_str())
                .map(str::to_owned),
            Self::Http(uri) | Self::Https(uri) => {
                let url = Url::parse(uri).ok()?;
                Path::new(url.path())
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_owned)
            }
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.display())
    }
}

impl From<PathBuf> for Location {
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<&Path> for Location {
    fn from(path: &Path) -> Self {
        Self::from_path(path)
    }
}

impl From<&PathBuf> for Location {
    fn from(path: &PathBuf) -> Self {
        Self::from_path(path)
    }
}

/// The scheme of an absolute URI, if `location` has one.
///
/// A Windows drive letter is one character before the colon, so `C:\music`
/// and `C:/music` stay paths.
fn scheme(location: &str) -> Option<&str> {
    let colon = location.find(':')?;
    if colon < 2 {
        return None;
    }
    let candidate = &location[..colon];
    let mut characters = candidate.chars();
    let first = characters.next()?;
    if !first.is_ascii_alphabetic()
        || !characters.all(|character| character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.'))
    {
        return None;
    }
    Some(candidate)
}

fn file_uri(location: &str) -> Result<PathBuf, String> {
    let rest = &location["file:".len()..];
    let rest = rest
        .strip_prefix("//")
        .ok_or_else(|| "file location must use file://".to_owned())?;
    let slash = rest.find('/');
    let authority = slash.map_or(rest, |slash| &rest[..slash]);
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(format!("file URI with authority {authority} is not local"));
    }
    let path = match slash {
        Some(slash) => &rest[slash..],
        None => {
            return Err("file URI has no local path".to_owned());
        }
    };
    if path.is_empty() || path == "/" {
        return Err("file URI has no media path".to_owned());
    }
    let decoded = percent_decode(path);
    Ok(PathBuf::from(strip_drive_root(decoded)))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            decoded.push(high << 4 | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

const fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A `file:///C:/…` URI has a leading slash before the drive letter.
#[cfg(windows)]
fn strip_drive_root(path: String) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return path[1..].to_owned();
    }
    path
}

#[cfg(not(windows))]
fn strip_drive_root(path: String) -> String {
    path
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn drive_letters_are_paths() {
        assert_eq!(
            Location::parse(r"C:\music\a.mp3").expect("a path"),
            Location::Path(PathBuf::from(r"C:\music\a.mp3"))
        );
        assert_eq!(
            Location::parse("C:/music/a.mp3").expect("a path"),
            Location::Path(PathBuf::from("C:/music/a.mp3"))
        );
    }

    #[test]
    fn file_uris_become_local_locations() {
        let location = Location::parse("file:///music/one%20two.mp3").expect("a file URI");
        assert!(
            location
                .local_path()
                .expect("a local path")
                .to_string_lossy()
                .ends_with("music/one two.mp3")
        );
        assert!(
            Location::parse("file://localhost/music/a.mp3")
                .expect("a localhost URI")
                .local_path()
                .is_some()
        );
    }

    #[test]
    fn hls_manifests_are_transport_backed() {
        let manifest = Location::from_path(&PathBuf::from("local.m3u8"));
        assert!(manifest.is_remote());
        let media = Location::from_path(&PathBuf::from("local.mp4"));
        assert!(!media.is_remote());
    }

    #[test]
    fn remote_uris_keep_their_scheme() {
        assert_eq!(
            Location::parse("https://example.invalid/a.mp3").expect("a URL"),
            Location::Https("https://example.invalid/a.mp3".to_owned())
        );
        assert_eq!(
            Location::parse("http://example.invalid/a.mp3").expect("a URL"),
            Location::Http("http://example.invalid/a.mp3".to_owned())
        );
    }

    #[test]
    fn remote_file_authorities_are_rejected() {
        let reason = Location::parse("file://server/share/a.mp3").expect_err("a remote authority");
        assert!(reason.contains("server"), "{reason}");
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_uri_loses_its_root_slash() {
        let location = Location::parse("file:///C:/music/a%20b.mp3").expect("a drive URI");
        assert_eq!(location, Location::File(PathBuf::from("C:/music/a b.mp3")));
    }
}
